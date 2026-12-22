//! `sheen fix-utf8`: stream a text file into a clean UTF-8 copy. Bytes that don't decode
//! become U+FFFD; no line is lost. Compressed input is read too (the output is plain text).

use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, bail};
use serde::Serialize;
use sheen_core::compress;
use sheen_core::decode::Decoder;
use sheen_core::encoding::{self, ScanOptions, TextEncoding};
use sheen_core::fmt::{bytes, thousands};
use sheen_core::path;

use crate::cli::{FixUtf8Args, GlobalOpts};
use crate::text;
use crate::ui::{Ui, show};

#[derive(Debug, Serialize)]
struct Summary {
    input: String,
    output: String,
    encoding: TextEncoding,
    bytes_read: u64,
    bytes_written: u64,
    replacements: u64,
}

pub(crate) fn run(args: &FixUtf8Args, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let input = path::normalize(&crate::history::resolve(&args.input)?)?;
    if !input.is_file() {
        bail!("{}: no such file", show(&input));
    }
    text::require_text(&input, "fix-utf8")?;
    let output = match &args.output {
        Some(o) => path::normalize(&o.to_string_lossy())?,
        None => text::utf8_target(&input),
    };
    if same_file(&input, &output) {
        bail!("the output must differ from the input");
    }
    if output.exists() && !args.force {
        bail!("{} exists (use --force to overwrite)", show(&output));
    }

    let enc = match text::encoding(args.from.as_deref())? {
        Some(e) => e,
        None => {
            let st = encoding::scan(&input, &ScanOptions::default())?;
            ui.info(format!("source encoding: {}", st.label()));
            st.encoding
        }
    };

    let part = part_path(&output);
    let result = transcode(&input, &part, enc, ui);
    let (read, written, repl) = match result {
        Ok(v) => v,
        Err(e) => {
            fs::remove_file(&part).ok();
            return Err(e);
        }
    };
    fs::rename(&part, &output)
        .with_context(|| format!("renaming {} to {}", show(&part), show(&output)))?;

    if ui.jsonl {
        let s = Summary {
            input: show(&input),
            output: show(&output),
            encoding: enc,
            bytes_read: read,
            bytes_written: written,
            replacements: repl,
        };
        println!("{}", serde_json::to_string(&s)?);
    } else {
        ui.info(format!(
            "{} read, {} bytes written to {}",
            bytes(read),
            thousands(written),
            show(&output)
        ));
        ui.info(format!("U+FFFD put in for bad bytes: {}", thousands(repl)));
    }
    Ok(ExitCode::SUCCESS)
}

fn transcode(
    input: &Path,
    part: &Path,
    enc: TextEncoding,
    ui: Ui,
) -> anyhow::Result<(u64, u64, u64)> {
    let mut opened = compress::open(input)?;
    let f = File::create(part).with_context(|| show(part))?;
    let mut w = BufWriter::with_capacity(4 << 20, f);
    let mut dec = Decoder::new(enc);
    let mut buf = vec![0u8; 16 << 20];
    let mut out = String::new();
    let (mut read, mut written) = (0u64, 0u64);
    let mut next_report = 1u64 << 30;
    loop {
        let n = compress::read_full(&mut *opened.reader as &mut dyn Read, &mut buf)
            .map_err(|e| sheen_core::Error::io(input, e))?;
        out.clear();
        dec.decode(&buf[..n], &mut out, n == 0);
        w.write_all(out.as_bytes()).with_context(|| show(part))?;
        read += n as u64;
        written += out.len() as u64;
        if read >= next_report {
            ui.progress(format!("{} read...", bytes(read)));
            next_report += 1 << 30;
        }
        if n == 0 {
            break;
        }
    }
    ui.progress_done();
    let f = w
        .into_inner()
        .map_err(|e| e.into_error())
        .with_context(|| show(part))?;
    f.sync_all().with_context(|| show(part))?;
    Ok((read, written, dec.replacements()))
}

fn part_path(output: &Path) -> PathBuf {
    let mut s = output.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}
