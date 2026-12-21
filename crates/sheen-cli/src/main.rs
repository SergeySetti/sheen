//! The `sheen` binary.

mod cli;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::{Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(code) => code,
        Err(e) => {
            // stdout carries results only; errors go to stderr.
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> anyhow::Result<ExitCode> {
    match &cli.command {
        Command::Analyze(_)
        | Command::Convert(_)
        | Command::FixUtf8(_)
        | Command::Schema(_)
        | Command::Head(_)
        | Command::Search(_)
        | Command::Sheet(_)
        | Command::Torrent(_)
        | Command::History(_) => Err(sheen_core::Error::NotImplemented(cli.command.name()).into()),
    }
}
