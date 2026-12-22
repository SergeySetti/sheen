//! Copies text to the clipboard with the tool the system has for it. On X11 and Wayland the
//! program that copied must stay alive to serve the text; `xclip` and `wl-copy` do that, a
//! short-lived `sheen` could not.

use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

/// Not `clip.exe`: it needs a BOM to read Unicode, and leaves it in the clipboard, where it
/// breaks the first line once pasted.
const SET: &str = "$r = New-Object IO.StreamReader([Console]::OpenStandardInput(), \
[Text.Encoding]::UTF8); Set-Clipboard -Value $r.ReadToEnd()";

pub(crate) fn copy(text: &str) -> anyhow::Result<()> {
    let tools: &[(&str, &[&str])] = if cfg!(windows) {
        &[(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", SET],
        )]
    } else if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    let mut last = None;
    for (tool, args) in tools {
        match pipe(tool, args, text.as_bytes()) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    match last {
        Some(e) if tools.len() == 1 => Err(e),
        _ => bail!("needs a working wl-copy, xclip or xsel"),
    }
}

fn pipe(tool: &str, args: &[&str], data: &[u8]) -> anyhow::Result<()> {
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| tool.to_string())?;
    let written = child.stdin.take().expect("piped").write_all(data);
    let status = child.wait()?;
    if !status.success() {
        bail!("{tool}: {status}");
    }
    written.with_context(|| tool.to_string())
}
