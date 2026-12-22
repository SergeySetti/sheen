//! `sheen ls`: the files that a path, folder, glob or archive stands for, one per line, so
//! the output can be piped into another command.

use std::io::Write;
use std::process::ExitCode;

use serde_json::json;
use sheen_core::compress;
use sheen_core::expand::Archives;
use sheen_core::fmt::{bytes, thousands};

use crate::cli::{GlobalOpts, LsArgs};
use crate::inputs;
use crate::ui::{Ui, show};

pub(crate) fn run(args: &LsArgs, global: &GlobalOpts) -> anyhow::Result<ExitCode> {
    let ui = Ui::new(global);
    let inputs = inputs::collect(
        global,
        &args.inputs,
        args.glob.as_deref(),
        Archives::Members,
        ui,
    )?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut total = 0;
    for f in &inputs.files {
        let size = compress::stat(f).0;
        total += size;
        let r = if ui.jsonl {
            writeln!(out, "{}", json!({ "path": show(f), "size_bytes": size }))
        } else {
            writeln!(out, "{}", show(f))
        };
        match r {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(ExitCode::SUCCESS),
            r => r?,
        }
    }
    match out.flush() {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(ExitCode::SUCCESS),
        r => r?,
    }
    let n = inputs.files.len() as u64;
    ui.info(format!(
        "{} file{}, {}",
        thousands(n),
        if n == 1 { "" } else { "s" },
        bytes(total)
    ));
    Ok(if inputs.failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
