//! The `sheen` binary.

mod analyze;
mod cli;
mod clipboard;
mod config;
mod convert;
mod csv;
mod fix_utf8;
mod grep;
mod head;
mod history;
mod inputs;
mod ls;
#[cfg(feature = "mongo")]
mod mongo;
mod render;
mod schema;
mod search;
mod sheet;
mod sheet_sql;
mod text;
mod torrent;
mod ui;

use std::process::ExitCode;

use crate::cli::{Cli, Command};

/// musl's allocator takes one lock for all threads, which made parsing several times slower.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    match config::parse().and_then(|cli| run(&cli)) {
        Ok(code) => code,
        Err(e) => {
            // stdout carries results only; errors go to stderr.
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> anyhow::Result<ExitCode> {
    let g = &cli.global;
    match &cli.command {
        Command::Analyze(a) => analyze::run(a, g),
        Command::Convert(a) => convert::run(a, g),
        Command::FixUtf8(a) => fix_utf8::run(a, g),
        Command::Head(a) => head::run(a, g),
        Command::Schema(a) => schema::run(a, g),
        Command::Search(a) => search::run(a, g),
        Command::Sheet(a) => sheet::run(a, g),
        Command::History(a) => history::run(a, g),
        Command::Torrent(a) => torrent::run(a, g),
        Command::Grep(a) => grep::run(a, g),
        Command::Ls(a) => ls::run(a, g),
    }
}
