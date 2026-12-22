//! The config file: defaults for command-line flags, `~/.config/sheen/config.yaml` (on Windows
//! `%APPDATA%\sheen\config.yaml`). `SHEEN_CONFIG=FILE` puts it elsewhere; `SHEEN_CONFIG=off`
//! and `--no-config` turn it off.
//!
//! ```yaml
//! threads: 8            # flags that every command has
//! convert:              # flags of one command
//!   compression: snappy
//!   batch: 50000
//! ```
//!
//! The values become clap's default values, so what is typed on the command line always wins
//! and is checked the same way.

use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::error::ErrorKind as Clap;
use clap::{Arg, ArgAction, Command, CommandFactory, FromArgMatches};
use etcetera::BaseStrategy;
use serde_yaml_ng::{Mapping, Value};

use crate::cli::Cli;
use crate::ui::show;

/// Flags that belong to one run and make no sense as a default.
const NOT_HERE: [&str; 7] = [
    "help",
    "version",
    "list",
    "output",
    "no_config",
    "clear",
    "list_tables",
];

/// Parses the command line on top of the config file.
pub(crate) fn parse() -> anyhow::Result<Cli> {
    let off = std::env::args_os()
        .take_while(|a| a != "--")
        .any(|a| a == "--no-config");
    let mut cmd = Cli::command();
    if !off && let Some(file) = file()? {
        match std::fs::read_to_string(&file) {
            Ok(text) => {
                cmd = apply(cmd, &text)
                    .with_context(|| format!("{} (--no-config ignores it)", show(&file)))?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| show(&file)),
        }
    }
    let m = cmd.get_matches();
    Ok(Cli::from_arg_matches(&m).unwrap_or_else(|e| e.exit()))
}

fn file() -> anyhow::Result<Option<PathBuf>> {
    match std::env::var_os("SHEEN_CONFIG") {
        Some(v) if v == "off" => Ok(None),
        Some(v) if !v.is_empty() => {
            let p = PathBuf::from(v);
            if !p.is_file() {
                bail!("SHEEN_CONFIG: {}: no such file", show(&p));
            }
            Ok(Some(p))
        }
        // Without a home folder there is no config either.
        _ => Ok(etcetera::choose_base_strategy()
            .ok()
            .map(|d| d.config_dir().join("sheen").join("config.yaml"))),
    }
}

/// Puts the settings of `text` into `cmd` as default values.
fn apply(mut cmd: Command, text: &str) -> anyhow::Result<Command> {
    let root: Value = serde_yaml_ng::from_str(text)?;
    let root = match root {
        Value::Null => return Ok(cmd),
        Value::Mapping(m) => m,
        _ => bail!("expected `name: value` lines"),
    };
    for (k, v) in &root {
        let key = key(k)?;
        if let Value::Mapping(section) = v {
            let Some(sub) = cmd.find_subcommand(&key) else {
                bail!("{key}: no such command");
            };
            let set = settings(&key, sub, section)?;
            for s in &set {
                check(&["sheen", &key], s, &format!("{key}.{}", s.flag))?;
            }
            cmd = cmd.mut_subcommand(&key, |c| {
                set.into_iter()
                    .fold(c, |c, s| c.mut_arg(&s.id, |a| s.default(a)))
            });
        } else if cmd.find_subcommand(&key).is_some() {
            if !v.is_null() {
                bail!("{key}: expected the command's flags, one per line below it");
            }
        } else {
            let arg = cmd.get_arguments().find(|a| a.get_long() == Some(&*key));
            let Some(arg) = arg.filter(|a| allowed(a)) else {
                bail!("{key}: no such flag for every command; put it under a command");
            };
            if let Some(s) = setting(arg, v).with_context(|| key.clone())? {
                check(&["sheen", "history"], &s, &key)?;
                cmd = cmd.mut_arg(&s.id, |a| s.default(a));
            }
        }
    }
    Ok(cmd)
}

/// A flag and its new default.
struct Setting {
    id: String,
    flag: String,
    values: Vec<String>,
    /// `true` or a count, for flags without a value.
    switch: bool,
}

impl Setting {
    /// clap keeps default values for as long as the program runs.
    fn default(&self, a: Arg) -> Arg {
        let leak = |s: &String| -> &'static str { Box::leak(s.clone().into_boxed_str()) };
        a.default_values(self.values.iter().map(leak).collect::<Vec<_>>())
    }
}

fn settings(command: &str, cmd: &Command, section: &Mapping) -> anyhow::Result<Vec<Setting>> {
    let mut out = Vec::new();
    for (k, v) in section {
        let key = key(k)?;
        let arg = cmd.get_arguments().find(|a| a.get_long() == Some(&*key));
        let Some(arg) = arg.filter(|a| allowed(a)) else {
            let mut known: Vec<&str> = cmd
                .get_arguments()
                .filter(|a| allowed(a))
                .filter_map(Arg::get_long)
                .collect();
            known.sort_unstable();
            bail!(
                "{command}.{key}: no such setting; `{command}` has {}",
                known.join(", ")
            );
        };
        out.extend(setting(arg, v).with_context(|| format!("{command}.{key}"))?);
    }
    Ok(out)
}

fn allowed(a: &Arg) -> bool {
    a.get_long().is_some() && !NOT_HERE.contains(&a.get_id().as_str())
}

/// `infer_rows` and `infer-rows` are the same.
fn key(k: &Value) -> anyhow::Result<String> {
    match k {
        Value::String(s) => Ok(s.replace('_', "-")),
        // YAML's own word for nothing, but here the flag `--null`.
        Value::Null => Ok("null".into()),
        _ => bail!("a name was expected, not {}", scalar(k).unwrap_or_default()),
    }
}

fn setting(arg: &Arg, v: &Value) -> anyhow::Result<Option<Setting>> {
    let switch = matches!(arg.get_action(), ArgAction::SetTrue | ArgAction::Count);
    let values = match (arg.get_action(), v) {
        (_, Value::Null) | (ArgAction::SetTrue, Value::Bool(false)) => return Ok(None),
        (ArgAction::SetTrue, Value::Bool(true)) => vec!["true".to_string()],
        (ArgAction::SetTrue, _) => bail!("expected true or false"),
        (ArgAction::Append, Value::Sequence(l)) => {
            l.iter().map(scalar).collect::<anyhow::Result<Vec<_>>>()?
        }
        (_, v) => vec![scalar(v)?],
    };
    Ok((!values.is_empty()).then(|| Setting {
        id: arg.get_id().to_string(),
        flag: arg.get_long().unwrap_or_default().to_string(),
        values,
        switch,
    }))
}

fn scalar(v: &Value) -> anyhow::Result<String> {
    Ok(match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => bail!("empty value; put a word like NULL in quotes"),
        _ => bail!("expected one value"),
    })
}

/// Lets clap check a value the way it checks a typed one. Other complaints, such as a missing
/// path, are not about the value.
fn check(command: &[&str], s: &Setting, name: &str) -> anyhow::Result<()> {
    if s.switch {
        return match s.values[0].parse::<u8>() {
            Err(_) if s.values[0] != "true" => bail!("{name}: expected a number"),
            _ => Ok(()),
        };
    }
    let mut args: Vec<String> = command.iter().map(|s| s.to_string()).collect();
    args.extend(s.values.iter().map(|v| format!("--{}={v}", s.flag)));
    match Cli::command().try_get_matches_from(args) {
        Err(e) if matches!(e.kind(), Clap::InvalidValue | Clap::ValueValidation) => {
            let text = e.to_string();
            let line = text.lines().next().unwrap_or_default();
            bail!("{name}: {}", line.trim_start_matches("error: "))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{self, Compression};

    fn with(yaml: &str, args: &[&str]) -> Cli {
        let cmd = apply(Cli::command(), yaml).unwrap();
        cmd.clone().debug_assert();
        Cli::from_arg_matches(&cmd.try_get_matches_from(args).unwrap()).unwrap()
    }

    fn convert(c: Cli) -> cli::ConvertArgs {
        match c.command {
            cli::Command::Convert(a) => *a,
            _ => panic!("not convert"),
        }
    }

    const YAML: &str = "threads: 3\nsilent: true\nconvert:\n  compression: snappy\n  infer_rows: \
                        50\n  null: ['\\N', 'NULL']\n  all-text: true\nsearch:\n";

    #[test]
    fn the_file_gives_defaults() {
        let c = with(YAML, &["sheen", "convert", "x"]);
        assert_eq!((c.global.threads, c.global.silent), (Some(3), true));
        let a = convert(c);
        assert_eq!(a.compression, Compression::Snappy);
        assert_eq!((a.infer_rows, a.all_text), (Some(50), true));
        assert_eq!(a.text.null, ["\\N", "NULL"]);
        assert_eq!(a.batch, 100_000);
    }

    #[test]
    fn the_command_line_wins() {
        let args = "sheen convert x --compression gzip -t 9 --null x --infer-rows 7";
        let c = with(YAML, &args.split(' ').collect::<Vec<_>>());
        assert_eq!(c.global.threads, Some(9));
        let a = convert(c);
        assert_eq!(a.compression, Compression::Gzip);
        assert_eq!(
            (a.infer_rows, a.text.null),
            (Some(7), vec!["x".to_string()])
        );
        // A default never conflicts with a typed flag.
        with("silent: true", &["sheen", "history", "-v"]);
        with(
            "convert:\n  skip-lines: 2",
            &["sheen", "convert", "x", "--preamble", "none"],
        );
    }

    #[test]
    fn mistakes_are_named() {
        for (yaml, why) in [
            ("convert:\n  bacth: 5", "convert.bacth: no such setting"),
            (
                "convert:\n  batch: many",
                "convert.batch: invalid value 'many'",
            ),
            (
                "convert:\n  compression: zip",
                "convert.compression: invalid value 'zip'",
            ),
            ("convert:\n  force: 3", "expected true or false"),
            ("convert:\n  output: x", "convert.output: no such setting"),
            ("batch: 5", "batch: no such flag for every command"),
            ("threads: x", "threads: invalid value 'x'"),
            ("nope:\n  a: 1", "nope: no such command"),
            ("convert:\n  null: [NULL]", "convert.null: empty value"),
            ("- a", "expected `name: value` lines"),
        ] {
            let e = format!("{:#}", apply(Cli::command(), yaml).unwrap_err());
            assert!(e.contains(why), "{yaml:?}: {e}");
        }
        assert!(apply(Cli::command(), "").is_ok());
    }
}
