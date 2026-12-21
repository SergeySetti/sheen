//! `sheen head` for text files: the first N lines, decoded. (Parquet comes with M2.)

use std::io::Write;
use std::process::ExitCode;

use serde::Serialize;
use sheen_core::compress;
use sheen_core::decode::Lines;
use sheen_core::encoding::{self, ScanOptions};

use crate::cli::{GlobalOpts, HeadArgs};
use crate::inputs;
use crate::text;
use crate::ui::{Ui, show};

#[derive(Debug, Serialize)]
struct Line<'a> {
    file: &'a str,
    line: usize,
    text: &'a str,
}

pub(crate) fn run(args: &HeadArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let inputs = inputs::collect(global, &args.inputs, None, ui)?;
    let mut failed = inputs.failed;
    let many = inputs.files.len() > 1;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for (k, path) in inputs.files.iter().enumerate() {
        let r = (|| -> anyhow::Result<()> {
            text::require_text(path, "head")?;
            let st = encoding::scan(
                path,
                &ScanOptions {
                    sample: 1 << 20,
                    ..Default::default()
                },
            )?;
            let name = show(path);
            if !ui.jsonl {
                ui.info(format!(
                    "{name}: {}, lines end {}",
                    st.label(),
                    st.line_endings()
                ));
                if many {
                    if k > 0 {
                        writeln!(out)?;
                    }
                    writeln!(out, "==> {name} <==")?;
                }
            }
            let opened = compress::open(path)?;
            for (i, line) in Lines::new(opened.reader, st.encoding)
                .take(args.rows)
                .enumerate()
            {
                let line = line.map_err(|e| sheen_core::Error::io(path, e))?;
                if ui.jsonl {
                    let l = Line {
                        file: &name,
                        line: i + 1,
                        text: &line,
                    };
                    writeln!(out, "{}", serde_json::to_string(&l)?)?;
                } else {
                    writeln!(out, "{line}")?;
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            // A closed pipe (`sheen head x | head -1`) is not an error.
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
            {
                return Ok(ExitCode::SUCCESS);
            }
            ui.error(format!("{e:#}"));
            failed += 1;
        }
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
