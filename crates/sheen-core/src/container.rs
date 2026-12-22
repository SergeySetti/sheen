//! Archives as inputs: zip, tar and compressed tar. A member is addressed by a path of its
//! own, `archive.zip!/data/1.txt`, which [`crate::compress::open`] opens like a file, so the
//! rest of sheen needs no special case. Nothing is unpacked, with one exception: a member of
//! a *compressed* tar that is read again goes to an anonymous temporary file, one member at a
//! time, since such an archive can only be read from the start.
//!
//! Member names come from files the user did not make. They are only used as labels here;
//! whoever derives an output path from one must go through [`safe_relative`].

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use crate::compress::{self, Compression, read_full};
use crate::{Error, Result};

/// Between the archive and the member in a path.
const SEP: &str = "!/";

/// Kind of an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// zip: members are read in any order.
    Zip,
    /// Plain tar: members are read in any order.
    Tar,
    /// Compressed tar: can only be read from the start.
    CompressedTar,
}

/// A file in an archive.
#[derive(Debug, Clone)]
pub struct Member {
    /// Its name, with `/`; no leading `/` or `./`.
    pub name: String,
    /// Its size, unpacked.
    pub size: u64,
    /// Place in the archive: zip index, or count of the files before it in a tar.
    index: usize,
    /// Where its bytes start (tar).
    offset: u64,
    /// Its first bytes (compressed tar), so that a look at them needs no second pass.
    head: Vec<u8>,
}

/// An archive that was opened and listed.
struct Archive {
    path: PathBuf,
    kind: Kind,
    members: Vec<Member>,
    by_name: HashMap<String, usize>,
    /// Why the list may be incomplete.
    damage: Option<String>,
    zip: Option<zip::ZipArchive<SharedFile>>,
    cursor: Arc<Mutex<Option<Cursor>>>,
}

static OPEN: LazyLock<Mutex<HashMap<PathBuf, Arc<Archive>>>> = LazyLock::new(Mutex::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Extensions of archives looked into when found in a folder or by a glob.
const EXTENSIONS: [&str; 10] = [
    ".zip", ".tar", ".tgz", ".tar.gz", ".tbz2", ".tar.bz2", ".txz", ".tar.xz", ".tzst", ".tar.zst",
];

/// Zip files that are documents or programs, not archives of data.
const NOT_ARCHIVES: [&str; 12] = [
    ".xlsx", ".xlsm", ".xlsb", ".docx", ".pptx", ".odt", ".ods", ".odp", ".epub", ".jar", ".apk",
    ".whl",
];

/// Does the name say that this is an archive?
pub fn has_archive_name(path: &Path) -> bool {
    ends_with(path, &EXTENSIONS)
}

fn ends_with(path: &Path, exts: &[&str]) -> bool {
    path.file_name().is_some_and(|n| {
        let n = n.to_string_lossy().to_ascii_lowercase();
        exts.iter().any(|e| n.ends_with(e))
    })
}

/// The kind of archive at `path`, from its content; `None` if it is something else.
pub fn detect(path: &Path) -> Result<Option<Kind>> {
    let mut magic = [0u8; 4];
    let mut f = File::open(path).map_err(|e| Error::io(path, e))?;
    let n = read_full(&mut f, &mut magic).map_err(|e| Error::io(path, e))?;
    if is_zip(&magic[..n]) {
        let document =
            ends_with(path, &NOT_ARCHIVES) || (!has_archive_name(path) && is_workbook(path));
        return Ok((!document).then_some(Kind::Zip));
    }
    drop(f);
    let mut o = compress::open(path)?;
    let mut block = [0u8; 512];
    match read_full(&mut o.reader, &mut block) {
        Ok(512) if is_tar_header(&block) => Ok(Some(if o.compression.is_compressed() {
            Kind::CompressedTar
        } else {
            Kind::Tar
        })),
        // Damaged compressed data is reported by whoever reads the file.
        _ => Ok(None),
    }
}

fn is_zip(b: &[u8]) -> bool {
    [b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"]
        .iter()
        .any(|m| b.starts_with(*m))
}

/// Is the file at `path` an Excel workbook (`.xlsx`, `.xlsm`), by what is in the zip file?
pub fn is_workbook(path: &Path) -> bool {
    let Ok(zip) = File::open(path).map(zip::ZipArchive::new) else {
        return false;
    };
    zip.is_ok_and(|z| {
        z.file_names().flatten().any(|n| {
            let n = n.trim_start_matches('/').to_ascii_lowercase();
            n.starts_with("xl/workbook") && n.ends_with(".xml")
        })
    })
}

/// Is this the start of an OLE file: an old Office document (`.xls`), or a protected one?
pub fn is_ole(head: &[u8]) -> bool {
    head.starts_with(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1")
}

/// Do these first 512 (decompressed) bytes belong to a zip or tar?
pub fn is_archive(head: &[u8]) -> bool {
    is_zip(head) || head.first_chunk().is_some_and(is_tar_header)
}

/// Every tar header holds a checksum of itself, with the checksum field taken as spaces.
fn is_tar_header(b: &[u8; 512]) -> bool {
    let field: String = b[148..156]
        .iter()
        .map(|&c| c as char)
        .filter(char::is_ascii_digit)
        .collect();
    let sum: u32 = b
        .iter()
        .enumerate()
        .map(|(i, &c)| u32::from(if (148..156).contains(&i) { b' ' } else { c }))
        .sum();
    b[0] != 0 && u32::from_str_radix(&field, 8) == Ok(sum)
}

/// `archive.zip` and `data/1.txt` → `archive.zip!/data/1.txt`.
pub fn join(archive: &Path, name: &str) -> PathBuf {
    let mut s: OsString = archive.as_os_str().to_owned();
    s.push(SEP);
    s.push(name);
    PathBuf::from(s)
}

/// Splits the path of a member into the archive, which exists, and the member's name.
/// `None` for an ordinary path.
pub fn split(path: &Path) -> Option<(PathBuf, String)> {
    let s = path.to_str()?;
    s.match_indices('!')
        .filter(|(i, _)| s[i + 1..].starts_with(['/', '\\']))
        .find(|(i, _)| Path::new(&s[..*i]).is_file())
        .map(|(i, _)| (PathBuf::from(&s[..i]), clean_name(&s[i + 2..])))
}

/// The file on disk behind `path`: the archive for a member, else `path` itself.
pub fn physical(path: &Path) -> PathBuf {
    split(path).map_or_else(|| path.to_path_buf(), |(a, _)| a)
}

fn clean_name(name: &str) -> String {
    let n = name.replace('\\', "/");
    let mut n = n.as_str();
    while let Some(r) = n.strip_prefix("./").or_else(|| n.strip_prefix('/')) {
        n = r;
    }
    n.to_string()
}

/// A member name as a relative path that stays inside the folder it is joined to and that
/// every system can create: no `..`, no drive, no characters Windows forbids.
pub fn safe_relative(name: &str) -> PathBuf {
    let mut p = PathBuf::new();
    for part in name.split(['/', '\\']) {
        let part: String = part
            .chars()
            .map(|c| {
                if "<>:\"|?*".contains(c) || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        // Windows drops dots and spaces at the end; this also takes out `.` and `..`.
        let part = part.trim_end_matches(['.', ' ']);
        if !part.is_empty() {
            p.push(part);
        }
    }
    if p.as_os_str().is_empty() {
        p.push("member");
    }
    p
}

/// The members of the archive at `path`: zip in natural order, tar in archive order. The
/// second value says why the list may be incomplete.
pub fn members(path: &Path) -> Result<(Vec<Member>, Option<String>)> {
    let a = archive(path)?;
    Ok((a.members.clone(), a.damage.clone()))
}

fn archive(path: &Path) -> Result<Arc<Archive>> {
    let key = std::fs::canonicalize(path).map_err(|e| Error::io(path, e))?;
    let mut open = lock(&OPEN);
    if let Some(a) = open.get(&key) {
        return Ok(a.clone());
    }
    let a = Arc::new(match detect(path)? {
        Some(Kind::Zip) => list_zip(path)?,
        Some(k) => list_tar(path, k)?,
        None => return Err(invalid(path, "not a zip or tar archive")),
    });
    open.insert(key, a.clone());
    Ok(a)
}

fn invalid(path: &Path, reason: impl Into<String>) -> Error {
    Error::Invalid {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

impl Archive {
    fn new(path: &Path, kind: Kind, mut members: Vec<Member>) -> Self {
        // A name that occurs again replaces the earlier file, as when unpacking.
        let mut last: HashMap<&str, usize> = HashMap::new();
        for m in &members {
            last.insert(&m.name, m.index);
        }
        let keep: Vec<bool> = members.iter().map(|m| last[&*m.name] == m.index).collect();
        let mut k = keep.iter();
        members.retain(|_| *k.next().expect("one per member"));
        if kind == Kind::Zip {
            members.sort_by(|a, b| crate::expand::natural_cmp(&a.name, &b.name));
        }
        let by_name = members
            .iter()
            .enumerate()
            .map(|(i, m)| (m.name.clone(), i))
            .collect();
        Self {
            path: path.to_path_buf(),
            kind,
            members,
            by_name,
            damage: None,
            zip: None,
            cursor: Arc::default(),
        }
    }

    fn find(&self, name: &str) -> Result<&Member> {
        match self.by_name.get(name) {
            Some(&i) => Ok(&self.members[i]),
            None => Err(Error::NotFound(join(&self.path, name))),
        }
    }
}

/// Members `name` stands for: the one with this name, those a glob matches, or, for a bare
/// file name, the only one called that.
pub(crate) fn select(
    path: &Path,
    name: &str,
    glob: impl Fn(&str) -> Result<Option<Vec<String>>>,
) -> Result<Vec<PathBuf>> {
    let a = archive(path)?;
    if a.by_name.contains_key(name) {
        return Ok(vec![join(path, name)]);
    }
    if let Some(found) = glob(name)? {
        if found.is_empty() {
            return Err(Error::NoMatch(join(path, name).display().to_string()));
        }
        return Ok(found.iter().map(|n| join(path, n)).collect());
    }
    let same: Vec<&Member> = a
        .members
        .iter()
        .filter(|m| m.name.rsplit('/').next() == Some(name))
        .collect();
    match same[..] {
        [one] => Ok(vec![join(path, &one.name)]),
        [] => Err(Error::NotFound(join(path, name))),
        [first, ..] => Err(invalid(
            path,
            format!(
                "{} members are called {name}; give the whole name, e.g. {}",
                same.len(),
                first.name
            ),
        )),
    }
}

/// Opens a member: its bytes as they are in the archive (a `.gz` member is still
/// compressed), and its size.
pub(crate) fn open(path: &Path, name: &str) -> Result<(Box<dyn Read + Send>, u64)> {
    let a = archive(path)?;
    let m = a.find(name)?;
    let label = || join(path, name);
    let r: Box<dyn Read + Send> = match a.kind {
        Kind::Zip => open_zip(&a, m).map_err(|e| match e {
            ZipOpen::Io(e) => Error::io(label(), e),
            ZipOpen::Unsupported(why) => invalid(&label(), why),
        })?,
        Kind::Tar => {
            let mut f = File::open(path).map_err(|e| Error::io(path, e))?;
            f.seek(SeekFrom::Start(m.offset))
                .map_err(|e| Error::io(path, e))?;
            Box::new(Exact {
                inner: f,
                left: m.size,
            })
        }
        Kind::CompressedTar => Box::new(SpoolReader {
            path: path.to_path_buf(),
            cursor: a.cursor.clone(),
            index: m.index,
            pos: 0,
        }),
    };
    Ok((r, m.size))
}

/// The unpacked size of a member; 0 if there is no such member.
pub(crate) fn size(path: &Path, name: &str) -> u64 {
    archive(path).map_or(0, |a| a.find(name).map_or(0, |m| m.size))
}

/// The first bytes of a member of a compressed tar, kept from when it was listed.
pub(crate) fn kept_head(path: &Path, name: &str) -> Option<Vec<u8>> {
    let a = archive(path).ok()?;
    let m = a.find(name).ok()?;
    (a.kind == Kind::CompressedTar).then(|| m.head.clone())
}

/// Reads exactly `left` bytes; less is an error, since a cut-off archive must not look like
/// a shorter file.
struct Exact<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.left.min(buf.len() as u64) as usize;
        if want == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(cut_off());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

fn cut_off() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the archive is cut off here")
}

// ---------------------------------------------------------------------------------- zip

/// One file handle read from many places at once.
#[derive(Clone)]
struct SharedFile {
    file: Arc<File>,
    pos: u64,
    len: u64,
}

impl SharedFile {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::io(path, e))?;
        let len = file.metadata().map_err(|e| Error::io(path, e))?.len();
        Ok(Self {
            file: Arc::new(file),
            pos: 0,
            len,
        })
    }
}

impl Read for SharedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(&*self.file, buf, self.pos)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(&*self.file, buf, self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SharedFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = pos.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.pos)
    }
}

fn list_zip(path: &Path) -> Result<Archive> {
    let shared = SharedFile::open(path)?;
    let bad = |e: zip::result::ZipError| invalid(path, format!("damaged zip archive: {e}"));
    let zip = zip::ZipArchive::new(shared).map_err(bad)?;
    let mut members = Vec::with_capacity(zip.len());
    for index in 0..zip.len() {
        let e = zip.by_index_data(index).map_err(bad)?;
        // Many tools write UTF-8 names without saying so.
        let name = match std::str::from_utf8(e.name_raw()) {
            Ok(n) => clean_name(n),
            Err(_) => clean_name(&e.name().map_err(bad)?),
        };
        if name.is_empty() || name.ends_with('/') {
            continue;
        }
        members.push(Member {
            name,
            size: e.size(),
            index,
            offset: 0,
            head: Vec::new(),
        });
    }
    let mut a = Archive::new(path, Kind::Zip, members);
    a.zip = Some(zip);
    Ok(a)
}

enum ZipOpen {
    Io(io::Error),
    Unsupported(String),
}

impl From<io::Error> for ZipOpen {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn open_zip(a: &Archive, m: &Member) -> Result<Box<dyn Read + Send>, ZipOpen> {
    // A clone shares the list of members.
    let mut zip = a.zip.clone().expect("set for zip");
    let e = zip
        .by_index_raw(m.index)
        .map_err(|e| ZipOpen::Unsupported(format!("damaged zip archive: {e}")))?;
    if e.encrypted() {
        return Err(ZipOpen::Unsupported(
            "encrypted; unpack it with its password first".into(),
        ));
    }
    // The number, not the variant: which variants exist depends on the features of `zip` that
    // any other crate in the build turns on.
    #[allow(deprecated)]
    let method = e.compression().to_u16();
    let start = e
        .data_start()
        .ok_or_else(|| ZipOpen::Unsupported("damaged zip archive".into()))?;
    let (packed, size, crc) = (e.compressed_size(), e.size(), e.crc32());
    drop(e);
    let mut file = zip.into_inner();
    file.seek(SeekFrom::Start(start))?;
    let raw = BufReader::with_capacity(
        256 << 10,
        Exact {
            inner: file,
            left: packed,
        },
    );
    let inner: Box<dyn Read + Send> = match method {
        0 => Box::new(raw),
        8 => Box::new(flate2::bufread::DeflateDecoder::new(raw)),
        9 => Box::new(deflate64::Deflate64Decoder::with_buffer(raw)),
        12 => Box::new(bzip2::bufread::BzDecoder::new(raw)),
        93 => Box::new(zstd::stream::read::Decoder::with_buffer(raw)?),
        95 => Box::new(liblzma::bufread::XzDecoder::new(raw)),
        n => {
            return Err(ZipOpen::Unsupported(format!(
                "packed with zip method {n}, which sheen can't read; unpack it first"
            )));
        }
    };
    Ok(Box::new(Checked {
        inner,
        left: size,
        crc,
        hash: crc32fast::Hasher::new(),
    }))
}

/// Checks the size and the checksum of a zip member once it is read to the end.
struct Checked {
    inner: Box<dyn Read + Send>,
    left: u64,
    crc: u32,
    hash: crc32fast::Hasher,
}

impl Read for Checked {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        let bad = |what| Err(io::Error::new(io::ErrorKind::InvalidData, what));
        match self.left.checked_sub(n as u64) {
            Some(l) => self.left = l,
            None => return bad("damaged zip member: longer than the archive says"),
        }
        if n == 0 {
            if self.left > 0 {
                return bad("damaged zip member: shorter than the archive says");
            }
            if self.hash.clone().finalize() != self.crc {
                return bad("damaged zip member: wrong checksum");
            }
        }
        Ok(n)
    }
}

// ---------------------------------------------------------------------------------- tar

/// A tar read from start to end, file by file. The `tar` crate reads each header (long
/// names, pax); the data is ours to read or skip, without its borrowed iterators.
struct TarStream {
    inner: Box<dyn Read + Send>,
    /// Bytes read from the start of the tar.
    pos: u64,
    /// Data of the current file not read yet.
    left: u64,
    /// Zeros after the data, up to a multiple of 512.
    pad: u64,
}

struct Counted<'a> {
    inner: &'a mut (dyn Read + Send),
    pos: &'a mut u64,
}

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        *self.pos += n as u64;
        Ok(n)
    }
}

impl TarStream {
    fn open(path: &Path, counter: Option<Arc<AtomicU64>>) -> Result<Self> {
        let inner = compress::open_counted(path, counter)?.reader;
        Ok(Self {
            inner,
            pos: 0,
            left: 0,
            pad: 0,
        })
    }

    /// Goes to the next regular file: its name and size.
    fn next_file(&mut self) -> io::Result<Option<(String, u64)>> {
        loop {
            let skip = self.left + self.pad;
            if skip > 0 {
                let n = io::copy(&mut self.inner.by_ref().take(skip), &mut io::sink())?;
                self.pos += n;
                // The padding of the last file may be missing.
                if n < self.left {
                    return Err(cut_off());
                }
            }
            (self.left, self.pad) = (0, 0);
            let mut ar = tar::Archive::new(Counted {
                inner: &mut *self.inner,
                pos: &mut self.pos,
            });
            let Some(e) = ar.entries()?.next().transpose()? else {
                return Ok(None);
            };
            let kind = e.header().entry_type();
            let sparse = kind.is_gnu_sparse();
            // What is stored of a sparse file is shorter than the file.
            let stored = if sparse {
                e.header().entry_size()?
            } else {
                e.size()
            };
            let name = clean_name(&String::from_utf8_lossy(&e.path_bytes()));
            drop(e);
            self.left = stored;
            self.pad = stored.next_multiple_of(512) - stored;
            if (kind.is_file() || kind.is_contiguous()) && !name.is_empty() {
                return Ok(Some((name, stored)));
            }
        }
    }

    /// Reads data of the current file.
    fn read_data(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = Exact {
            inner: &mut *self.inner,
            left: self.left,
        }
        .read(buf)?;
        self.left -= n as u64;
        self.pos += n as u64;
        Ok(n)
    }
}

/// Bytes kept of each member of a compressed tar when listing it.
const HEAD: usize = 512;

fn list_tar(path: &Path, kind: Kind) -> Result<Archive> {
    let mut t = TarStream::open(path, None)?;
    let mut members = Vec::new();
    let mut damage = None;
    let file = SharedFile::open(path)?;
    loop {
        match t.next_file() {
            Ok(Some((name, size))) => {
                let offset = t.pos;
                let mut head = Vec::new();
                if kind == Kind::CompressedTar {
                    head = vec![0; HEAD.min(size as usize)];
                    let n = read_full(&mut Data(&mut t), &mut head).unwrap_or(0);
                    head.truncate(n);
                }
                members.push(Member {
                    name,
                    size,
                    index: members.len(),
                    offset,
                    head,
                });
            }
            Ok(None) => break,
            Err(e) if members.is_empty() => return Err(Error::io(path, e)),
            Err(e) => {
                damage = Some(format!("damaged after {} files: {e}", members.len()));
                break;
            }
        }
        if kind == Kind::Tar {
            // Skip the data without reading it.
            let to = t.pos + t.left + t.pad;
            if to > file.len {
                damage = Some(format!("cut off inside file {}", members.len()));
                break;
            }
            let mut at = file.clone();
            at.pos = to;
            t = TarStream {
                inner: Box::new(at),
                pos: to,
                left: 0,
                pad: 0,
            };
        }
    }
    let mut a = Archive::new(path, kind, members);
    a.damage = damage;
    Ok(a)
}

struct Data<'a>(&'a mut TarStream);

impl Read for Data<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_data(buf)
    }
}

/// Reads a tar once from start to end and hands over each file: name, size, data. `f` returns
/// `false` to stop. For one look at everything this beats [`open`]: no list first, and
/// nothing goes to a temporary file. Bytes read from disk are added to `counter`.
pub fn stream(
    path: &Path,
    counter: Option<Arc<AtomicU64>>,
    mut f: impl FnMut(&str, u64, &mut (dyn Read + Send)) -> bool,
) -> Result<()> {
    let mut t = TarStream::open(path, counter)?;
    while let Some((name, size)) = t.next_file().map_err(|e| Error::io(path, e))? {
        if !f(&name, size, &mut Data(&mut t)) {
            break;
        }
    }
    Ok(())
}

/// Where the one pass over a compressed tar is, and what was read of the current member.
struct Cursor {
    tar: TarStream,
    /// The member the cursor is at.
    index: usize,
    /// What was read of it so far.
    spool: File,
    have: u64,
}

/// Reads one member of a compressed tar. Members read in archive order take one pass; going
/// back to an earlier one starts over.
struct SpoolReader {
    path: PathBuf,
    cursor: Arc<Mutex<Option<Cursor>>>,
    index: usize,
    pos: u64,
}

impl Read for SpoolReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut guard = lock(&self.cursor);
        if guard.as_ref().is_none_or(|c| c.index > self.index) {
            let tar = TarStream::open(&self.path, None).map_err(io::Error::other)?;
            *guard = Some(Cursor::start(tar)?);
        }
        let c = guard.as_mut().expect("set above");
        let r = c.go_to(self.index).and_then(|()| c.read_at(self.pos, buf));
        match r {
            Ok(n) => {
                self.pos += n as u64;
                Ok(n)
            }
            Err(e) => {
                // Its place in the stream is no longer known.
                *guard = None;
                Err(e)
            }
        }
    }
}

impl Cursor {
    fn start(mut tar: TarStream) -> io::Result<Self> {
        tar.next_file()?.ok_or_else(cut_off)?;
        Ok(Self {
            tar,
            index: 0,
            spool: tempfile::tempfile()?,
            have: 0,
        })
    }

    fn go_to(&mut self, index: usize) -> io::Result<()> {
        while self.index < index {
            self.tar.next_file()?.ok_or_else(cut_off)?;
            self.index += 1;
            if self.have > 0 {
                self.spool.set_len(0)?;
                self.have = 0;
            }
        }
        Ok(())
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        if pos < self.have {
            self.spool.seek(SeekFrom::Start(pos))?;
            let want = (self.have - pos).min(buf.len() as u64) as usize;
            return self.spool.read(&mut buf[..want]);
        }
        // A reader is never ahead of what was read, unless another one started over.
        while self.have < pos {
            let mut skip = vec![0; (pos - self.have).min(1 << 20) as usize];
            if self.pull(&mut skip)? == 0 {
                return Ok(0);
            }
        }
        self.pull(buf)
    }

    fn pull(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.tar.read_data(buf)?;
        self.spool.seek(SeekFrom::Start(self.have))?;
        self.spool.write_all(&buf[..n])?;
        self.have += n as u64;
        Ok(n)
    }
}

/// The compression and first bytes of a member from its kept head, if they are enough.
pub(crate) fn peek(path: &Path, want: usize) -> Option<(Compression, Vec<u8>)> {
    let (a, name) = split(path)?;
    let head = kept_head(&a, &name)?;
    let c = Compression::detect(&head);
    if !c.is_compressed() {
        return Some((c, head));
    }
    let mut out = vec![0; want];
    let (mut r, _) = compress::wrap(io::Cursor::new(head)).ok()?;
    (read_full(&mut r, &mut out).ok()? == want).then_some((c, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(tag: &str) -> Vec<u8> {
        (0..40_000)
            .flat_map(|i| format!("{tag} line {i}\n").into_bytes())
            .collect()
    }

    fn files() -> Vec<(String, Vec<u8>)> {
        let long = format!("{}/long.txt", "d".repeat(150));
        vec![
            ("data/2.txt".into(), big("two")),
            ("data/10.txt".into(), b"ten".to_vec()),
            ("empty.txt".into(), vec![]),
            (long, big("long")),
            ("имя.txt".into(), b"x".to_vec()),
        ]
    }

    fn tar_bytes() -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut dir = tar::Header::new_gnu();
        dir.set_entry_type(tar::EntryType::Directory);
        dir.set_size(0);
        b.append_data(&mut dir, "data/", &[][..]).unwrap();
        for (n, d) in files() {
            let mut h = tar::Header::new_gnu();
            h.set_size(d.len() as u64);
            h.set_mode(0o644);
            b.append_data(&mut h, n, &d[..]).unwrap();
        }
        b.into_inner().unwrap()
    }

    fn read(p: &Path) -> Vec<u8> {
        let mut v = Vec::new();
        compress::open(p)
            .unwrap()
            .reader
            .read_to_end(&mut v)
            .unwrap();
        v
    }

    #[test]
    fn tar_plain_and_compressed() {
        let d = tempfile::tempdir().unwrap();
        for (name, bytes, kind) in [
            ("a.tar", tar_bytes(), Kind::Tar),
            (
                "a.tar.zst",
                zstd::encode_all(&tar_bytes()[..], 1).unwrap(),
                Kind::CompressedTar,
            ),
        ] {
            let p = d.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            assert_eq!(detect(&p).unwrap(), Some(kind));
            let (list, damage) = members(&p).unwrap();
            assert_eq!(damage, None);
            let got: Vec<_> = list.iter().map(|m| (m.name.clone(), m.size)).collect();
            let want: Vec<_> = files()
                .into_iter()
                .map(|(n, b)| (n, b.len() as u64))
                .collect();
            assert_eq!(got, want);
            // Forwards, again, and backwards.
            let all = files();
            for (n, b) in all.iter().chain(all.iter().rev()).chain(all.iter()) {
                assert_eq!(&read(&join(&p, n)), b, "{name} {n}");
            }
            // Two readers of different members, taking turns.
            let mut x = compress::open(&join(&p, &all[0].0)).unwrap().reader;
            let mut y = compress::open(&join(&p, &all[3].0)).unwrap().reader;
            let (mut xs, mut ys) = (vec![0; 100_000], vec![0; 100_000]);
            for k in 0..4 {
                read_full(&mut x, &mut xs[k * 25_000..][..25_000]).unwrap();
                read_full(&mut y, &mut ys[k * 25_000..][..25_000]).unwrap();
            }
            assert_eq!(xs, all[0].1[..100_000]);
            assert_eq!(ys, all[3].1[..100_000]);

            let mut seen = Vec::new();
            stream(&p, None, |n, _, r| {
                let mut v = Vec::new();
                r.read_to_end(&mut v).unwrap();
                seen.push((n.to_string(), v));
                true
            })
            .unwrap();
            assert_eq!(seen, files());
        }
    }

    #[test]
    fn cut_off_tar_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cut.tar");
        let mut b = tar_bytes();
        b.truncate(300_000);
        std::fs::write(&p, b).unwrap();
        let (list, damage) = members(&p).unwrap();
        assert!(!list.is_empty());
        let last = join(&p, &list.last().unwrap().name);
        let r = compress::open(&last)
            .unwrap()
            .reader
            .read_to_end(&mut Vec::new());
        assert!(damage.is_some() || r.is_err());
    }

    #[test]
    fn names() {
        assert_eq!(clean_name("./a\\b.txt"), "a/b.txt");
        assert_eq!(clean_name("/etc/x"), "etc/x");
        let safe = |n| safe_relative(n).to_string_lossy().replace('\\', "/");
        assert_eq!(safe("a/b.txt"), "a/b.txt");
        assert_eq!(safe("../../etc/passwd"), "etc/passwd");
        assert_eq!(safe("C:\\x\\..\\y?.txt"), "C_/x/y_.txt");
        assert_eq!(safe(".."), "member");
        assert_eq!(split(Path::new("no-such.zip!/x")), None);
    }

    #[test]
    fn plain_text_is_no_tar() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.csv");
        std::fs::write(&p, "id,name\n1,2\n".repeat(200)).unwrap();
        assert_eq!(detect(&p).unwrap(), None);
    }
}
