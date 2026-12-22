//! `sheen torrent`: the files inside `.torrent` files, as CSV or JSON Lines.

use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, bail};
use serde_json::json;
use sheen_core::compress;
use sheen_core::decode::decode_all;
use sheen_core::encoding::TextEncoding;
use sheen_core::expand::Archives;
use sheen_core::fmt::thousands;
use sheen_torrent::{Torrent, human_size};

use crate::cli::{GlobalOpts, TorrentArgs};
use crate::ui::{Ui, about, show};
use crate::{csv, inputs, text};

/// Torrents are small; anything larger is another kind of file.
const MAX_SIZE: u64 = 256 << 20;

const COLUMNS: [&str; 8] = [
    "torrent_name",
    "info_hash",
    "file_index",
    "path",
    "size_bytes",
    "size_human",
    "magnet",
    "info_hash_v2",
];

pub(crate) fn run(args: &TorrentArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let ext = args.output.as_deref().and_then(Path::extension);
    let jsonl = match (&args.output, ext) {
        (None, _) => ui.jsonl,
        (_, Some(e)) if e.eq_ignore_ascii_case("jsonl") => true,
        (_, Some(e)) if e.eq_ignore_ascii_case("csv") => false,
        (Some(o), _) => bail!("{}: the output must end in .csv or .jsonl", show(o)),
    };
    if let Some(o) = &args.output
        && o.exists()
        && !args.force
    {
        bail!("{} exists (use --force to overwrite)", show(o));
    }
    let inputs = inputs::collect(global, &args.inputs, None, Archives::Members, ui)?;
    let mut failed = inputs.failed;
    let mut out = Vec::new();
    if !jsonl {
        csv::row(&mut out, &COLUMNS);
    }
    let mut torrents: Vec<Torrent> = Vec::new();
    for f in &inputs.files {
        // In folders and archives, only what is called a torrent.
        let is_torrent = f
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
        if !is_torrent && !inputs.named.contains(f) {
            continue;
        }
        match read(f) {
            Ok(t) => {
                list(&t, args.padding, jsonl, &mut out);
                let files = t.files.iter().filter(|x| args.padding || !x.padding);
                let (n, size) =
                    files.fold((0u64, 0u64), |(n, s), x| (n + 1, s.saturating_add(x.size)));
                ui.info(format!(
                    "{}: {} file{}, {} ({} bytes), info-hash {}",
                    show(f),
                    thousands(n),
                    if n == 1 { "" } else { "s" },
                    human_size(size),
                    thousands(size),
                    t.info_hash()
                ));
                torrents.push(t);
            }
            Err(e) => {
                ui.error(about(f, &e));
                failed += 1;
            }
        }
    }
    if torrents.is_empty() {
        if failed == 0 {
            bail!("no .torrent files found");
        }
        return Ok(ExitCode::FAILURE);
    }
    match &args.output {
        Some(o) => {
            let part = text::part_path(o);
            std::fs::write(&part, &out).with_context(|| show(&part))?;
            std::fs::rename(&part, o).with_context(|| show(o))?;
            ui.info(format!("written to {}", show(o)));
        }
        None => match std::io::stdout().write_all(&out) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            r => r?,
        },
    }
    #[cfg(feature = "mongo")]
    crate::mongo::torrents(&args.mongo, &torrents, args.padding, ui)?;
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn read(path: &Path) -> anyhow::Result<Torrent> {
    let mut data = Vec::new();
    compress::open(path)?
        .reader
        .take(MAX_SIZE + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_SIZE {
        bail!("too large for a torrent");
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    // Old torrents name their code page in `encoding`.
    let decode = |b: &[u8], enc: &str| {
        let enc = TextEncoding::from_label(enc).ok()?;
        let (s, bad) = decode_all(enc, b);
        (bad == 0).then_some(s)
    };
    Ok(Torrent::parse(&data, &stem, &decode)?)
}

fn list(t: &Torrent, padding: bool, jsonl: bool, out: &mut Vec<u8>) {
    let magnet = t.magnet();
    let hash2 = t.hash_v2.as_deref();
    let files = t.files.iter().filter(|f| padding || !f.padding);
    for (i, f) in files.enumerate() {
        let human = human_size(f.size);
        if jsonl {
            let v = json!({
                "torrent_name": t.name, "info_hash": t.info_hash(), "file_index": i,
                "path": f.path, "size_bytes": f.size, "size_human": human, "magnet": magnet,
                "info_hash_v2": hash2,
            });
            out.extend_from_slice(v.to_string().as_bytes());
            out.push(b'\n');
        } else {
            csv::row(
                out,
                &[
                    &t.name,
                    t.info_hash(),
                    &i.to_string(),
                    &f.path,
                    &f.size.to_string(),
                    &human,
                    &magnet,
                    hash2.unwrap_or_default(),
                ],
            );
        }
    }
}
