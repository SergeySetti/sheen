//! Collects the input paths of a command: arguments, `-l FILE`, and stdin when it is piped.

use std::fs::File;
use std::io::{BufReader, IsTerminal};
use std::path::PathBuf;

use anyhow::{Context, bail};
use sheen_core::expand::{self, Archives};
use sheen_core::{container, path};

use crate::cli::GlobalOpts;
use crate::history;
use crate::ui::{Ui, show};

/// The files to work on, and how many arguments failed (already reported on stderr).
#[derive(Debug)]
pub(crate) struct Inputs {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) failed: usize,
    /// Files the arguments name themselves, not found in a folder, by a glob or in a list.
    pub(crate) named: Vec<PathBuf>,
}

/// Arguments, then the `-l` list; stdin only when neither gave anything and it is not a
/// terminal. Folders and globs are expanded; an argument `@N` is history entry N.
pub(crate) fn collect(
    global: &GlobalOpts,
    args: &[String],
    filter: Option<&str>,
    archives: Archives,
    ui: Ui,
) -> anyhow::Result<Inputs> {
    let mut all = Vec::with_capacity(args.len());
    let mut failed = 0;
    for a in args {
        match history::resolve(a) {
            Ok(p) => all.push(p),
            Err(e) => {
                ui.error(format!("{e:#}"));
                failed += 1;
            }
        }
    }
    let named = all
        .iter()
        .filter_map(|a| path::normalize(a).ok())
        .filter(|p| container::physical(p).is_file())
        .collect();
    if let Some(list) = &global.list {
        let f = File::open(list).with_context(|| format!("{}", list.display()))?;
        all.extend(
            expand::read_list(BufReader::new(f)).with_context(|| list.display().to_string())?,
        );
    }
    if all.is_empty() && failed == 0 && !std::io::stdin().is_terminal() {
        all.extend(expand::read_list(std::io::stdin().lock()).context("stdin")?);
    }
    if all.is_empty() && failed == 0 {
        bail!("no input: give paths, folders or globs, or -l FILE, or pipe paths on stdin");
    }
    let ex = expand::expand_with(&all, filter, archives)?;
    for e in &ex.errors {
        ui.error(e);
    }
    Ok(Inputs {
        files: ex.files,
        failed: failed + ex.errors.len(),
        named,
    })
}

/// The one file an argument names: a path, `@N`, or an archive member.
pub(crate) fn one(arg: &str) -> anyhow::Result<PathBuf> {
    let p = path::normalize(&history::resolve(arg)?)?;
    if p.is_file() {
        if container::detect(&p)?.is_some() {
            bail!(
                "{}: an archive; name one file in it, e.g. {}!/data.csv (`sheen ls` lists them)",
                show(&p),
                show(&p)
            );
        }
        return Ok(p);
    }
    if container::split(&p).is_none() {
        bail!("{}: no such file", show(&p));
    }
    let mut ex = expand::expand(&[p.to_string_lossy().into_owned()], None)?;
    match (ex.errors.pop(), &ex.files[..]) {
        (Some(e), _) => Err(e.into()),
        (None, [one]) => Ok(one.clone()),
        (None, many) => bail!("{}: {} files; name one", show(&p), many.len()),
    }
}
