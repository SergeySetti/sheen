//! Command-line interface: every subcommand and flag of the target interface in README.md.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Put a shine on raw data dumps.
#[derive(Debug, Parser)]
#[command(name = "sheen", version, about, long_about = None, propagate_version = true)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) global: GlobalOpts,

    #[command(subcommand)]
    pub(crate) command: Command,
}

/// Flags accepted by every subcommand.
#[derive(Debug, Args)]
pub(crate) struct GlobalOpts {
    /// Read input paths from FILE, one per line (stdin works the same way)
    #[arg(short = 'l', long = "list", value_name = "FILE", global = true)]
    pub(crate) list: Option<PathBuf>,

    /// Machine-readable JSON Lines output
    #[arg(short = 'j', long, global = true)]
    pub(crate) jsonl: bool,

    /// Results only, with no banner or log lines
    #[arg(long, global = true, conflicts_with_all = ["verbose", "debug"])]
    pub(crate) silent: bool,

    /// More logging (repeat for more)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub(crate) verbose: u8,

    /// Debug logging
    #[arg(long, global = true)]
    pub(crate) debug: bool,

    /// Live progress and, at the end, a per-phase time breakdown
    #[arg(long, global = true)]
    pub(crate) stats: bool,

    /// Worker threads (default: number of CPUs)
    #[arg(short = 't', long, value_name = "N", global = true)]
    pub(crate) threads: Option<usize>,

    /// Ignore the config file
    #[arg(long, global = true)]
    pub(crate) no_config: bool,
}

/// Where results are saved in MongoDB.
#[cfg(feature = "mongo")]
#[derive(Debug, Args)]
#[command(next_help_heading = "MongoDB")]
pub(crate) struct MongoArgs {
    /// Also save the results to this database; what is there already isn't added twice
    #[arg(long, value_name = "NAME")]
    pub(crate) mongo_db: Option<String>,

    /// Collection (default: torrent_files or parquet_files)
    #[arg(long, value_name = "NAME", requires = "mongo_db")]
    pub(crate) mongo_collection: Option<String>,

    /// Server (default: MONGO_URI from the environment or .env, else the local one)
    #[arg(
        long,
        value_name = "URI",
        requires = "mongo_db",
        hide_default_value = true
    )]
    pub(crate) mongo_uri: Option<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Check files: encoding, format, CSV dialect, preamble and header; print the command to run next
    Analyze(AnalyzeArgs),
    /// Convert any supported input to Parquet
    Convert(Box<ConvertArgs>),
    /// Stream a text file into a clean UTF-8 copy
    #[command(name = "fix-utf8")]
    FixUtf8(FixUtf8Args),
    /// Columns and types of Parquet files (footer only), SQLite databases, MySQL dumps and Excel workbooks
    Schema(SchemaArgs),
    /// First N rows of a Parquet file, SQLite table or Excel sheet, or first N lines of a text file
    Head(HeadArgs),
    /// Search across Parquet files, folders and globs
    Search(SearchArgs),
    /// Search the lines of text files, compressed or inside archives
    Grep(GrepArgs),
    /// List the files a folder, glob or archive stands for
    Ls(LsArgs),
    /// A DuckDB SQL cheat sheet for one Parquet file and its real column names
    Sheet(SheetArgs),
    /// List the files inside .torrent files (v1 and v2)
    Torrent(TorrentArgs),
    /// Past analyses, newest first; `@N` reopens one wherever a path is expected
    History(HistoryArgs),
}

/// How delimited text is read: encoding, dialect, preamble and header (docs/PLAN.md §3).
#[derive(Debug, Args)]
#[command(next_help_heading = "Text input")]
pub(crate) struct TextOpts {
    /// Source encoding, e.g. cp1251 (default: detected)
    #[arg(long, value_name = "ENCODING")]
    pub(crate) from: Option<String>,

    /// Field delimiter (default: detected), e.g. ',' ';' '|' or '\t'
    #[arg(short = 'd', long, value_name = "CHAR")]
    pub(crate) delimiter: Option<String>,

    /// Skip exactly N lines before the data (turns preamble detection off)
    #[arg(long, value_name = "N", conflicts_with = "preamble")]
    pub(crate) skip_lines: Option<u64>,

    /// The header is on line N (1-based)
    #[arg(long, value_name = "N", conflicts_with = "no_header")]
    pub(crate) header_line: Option<u64>,

    /// The data has no header line; columns are named col_1 ... col_N
    #[arg(long)]
    pub(crate) no_header: bool,

    /// Skip lines that start with this prefix anywhere in the file
    #[arg(long, value_name = "PREFIX")]
    pub(crate) comment: Option<String>,

    /// Preamble detection
    #[arg(long, value_enum, default_value_t = Preamble::Auto)]
    pub(crate) preamble: Preamble,

    /// Treat this token as null, e.g. '\N' or '\Z' (repeatable)
    #[arg(long, value_name = "TOKEN")]
    pub(crate) null: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Preamble {
    /// Find junk lines before the header by field-count stability
    Auto,
    /// The first line is the header (or data, with --no-header)
    None,
}

#[derive(Debug, Args)]
pub(crate) struct AnalyzeArgs {
    /// Files, folders or globs to check
    #[arg(value_name = "PATH")]
    pub(crate) inputs: Vec<String>,

    /// Scan all bytes, not only the first 8 MB
    #[arg(long)]
    pub(crate) full: bool,

    /// Force the input format
    #[arg(short = 'f', long, value_enum)]
    pub(crate) format: Option<Format>,

    /// Don't put the files into the history
    #[arg(long)]
    pub(crate) no_history: bool,

    #[command(flatten)]
    pub(crate) text: TextOpts,

    #[cfg(feature = "mongo")]
    #[command(flatten)]
    pub(crate) mongo: MongoArgs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Format {
    Csv,
    Tsv,
    Json,
    Jsonl,
    Pgcopy,
    Sqlite,
    Mysql,
    Xlsx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Compression {
    Zstd,
    Snappy,
    Lz4,
    Gzip,
    None,
}

#[derive(Debug, Args)]
pub(crate) struct ConvertArgs {
    /// Files, folders, globs or archives to convert
    #[arg(value_name = "PATH")]
    pub(crate) inputs: Vec<String>,

    /// Output file or folder
    #[arg(short = 'o', long, value_name = "PATH")]
    pub(crate) output: Option<PathBuf>,

    /// Force the input format (default: detected from content)
    #[arg(short = 'f', long, value_enum)]
    pub(crate) format: Option<Format>,

    /// Only take inputs matching this glob, e.g. '*.gz'
    #[arg(long, value_name = "GLOB")]
    pub(crate) glob: Option<String>,

    /// Column names, comma-separated (for inputs without a header)
    #[arg(long, value_name = "A,B,C", value_delimiter = ',')]
    pub(crate) names: Vec<String>,

    /// Make every column a string; skip type inference
    #[arg(long)]
    pub(crate) all_text: bool,

    /// Rows to read for type inference
    #[arg(long, value_name = "N")]
    pub(crate) infer_rows: Option<usize>,

    /// JSON: keep only the object under this key, e.g. _source
    #[arg(long, value_name = "KEY")]
    pub(crate) source_key: Option<String>,

    /// JSON: flatten nested keys to dotted column names
    #[arg(long)]
    pub(crate) flatten: bool,

    /// SQLite, MySQL dump, Excel: convert only this table or sheet (repeatable; default: all)
    #[arg(
        long,
        visible_alias = "sheet",
        value_name = "NAME",
        conflicts_with = "query"
    )]
    pub(crate) table: Vec<String>,

    /// SQLite: convert the result of this SELECT (needs -o FILE.parquet)
    #[arg(short = 'q', long, value_name = "SQL")]
    pub(crate) query: Option<String>,

    /// SQLite, MySQL dump, Excel: list tables or sheets and exit
    #[arg(long)]
    pub(crate) list_tables: bool,

    /// Start a new part file every N rows
    #[arg(long, value_name = "N")]
    pub(crate) partition_rows: Option<u64>,

    /// Start a new part file when its rows reach this size in memory (Arrow), e.g. 4G
    #[arg(long, value_name = "SIZE")]
    pub(crate) partition_mem: Option<String>,

    /// Parquet codec
    #[arg(long, value_enum, default_value_t = Compression::Zstd)]
    pub(crate) compression: Compression,

    /// Rows per batch and row group
    #[arg(long, value_name = "N", default_value_t = 100_000)]
    pub(crate) batch: usize,

    /// Continue an interrupted partitioned run from its NAME.parquet.progress.json
    #[arg(long)]
    pub(crate) resume: bool,

    /// Overwrite existing outputs
    #[arg(long)]
    pub(crate) force: bool,

    /// Exit with code 2 if any row went to the .rejects file
    #[arg(long)]
    pub(crate) fail_on_rejects: bool,

    #[command(flatten)]
    pub(crate) text: TextOpts,
}

#[derive(Debug, Args)]
pub(crate) struct FixUtf8Args {
    /// Text file to repair
    #[arg(value_name = "PATH")]
    pub(crate) input: String,

    /// Output file (default: NAME.utf8.EXT)
    #[arg(short = 'o', long, value_name = "PATH")]
    pub(crate) output: Option<PathBuf>,

    /// Source encoding, e.g. cp1251 (default: detected)
    #[arg(long, value_name = "ENCODING")]
    pub(crate) from: Option<String>,

    /// Overwrite an existing output
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SchemaArgs {
    /// Parquet, SQLite, MySQL dump or Excel files, folders or globs
    #[arg(value_name = "PATH")]
    pub(crate) inputs: Vec<String>,

    /// Only show columns whose name or type contains this text (any case)
    #[arg(long, value_name = "TEXT")]
    pub(crate) filter: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct HeadArgs {
    /// Files to show
    #[arg(value_name = "PATH")]
    pub(crate) inputs: Vec<String>,

    /// Number of rows
    #[arg(short = 'n', long, value_name = "N", default_value_t = 10)]
    pub(crate) rows: usize,

    /// SQLite, Excel: only this table or sheet (default: all)
    #[arg(long, visible_alias = "sheet", value_name = "NAME")]
    pub(crate) table: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct SearchArgs {
    /// Paths to search, then the query last; `a|b` means a OR b.
    /// With paths from stdin or -l, give only the query.
    #[arg(value_name = "PATH... QUERY", required = true, num_args = 1..)]
    pub(crate) args: Vec<String>,

    /// Search only these columns (repeatable; nested: emails.email)
    #[arg(short = 'c', long = "column", value_name = "NAME")]
    pub(crate) columns: Vec<String>,

    /// Case-insensitive
    #[arg(short = 'i', long)]
    pub(crate) ignore_case: bool,

    /// Stop after N matches
    #[arg(short = 'n', long, value_name = "N")]
    pub(crate) limit: Option<u64>,

    /// The query is a regular expression
    #[arg(long, conflicts_with_all = ["exact", "prefix"])]
    pub(crate) regex: bool,

    /// Whole-value match (uses statistics and bloom filters to skip row groups)
    #[arg(long, conflicts_with = "prefix")]
    pub(crate) exact: bool,

    /// Prefix match (uses statistics to skip row groups)
    #[arg(long)]
    pub(crate) prefix: bool,

    /// Keep results in file and row order (slower)
    #[arg(long)]
    pub(crate) ordered: bool,

    /// Only search files matching this glob
    #[arg(long, value_name = "GLOB")]
    pub(crate) glob: Option<String>,

    /// Write matches to a .csv, .jsonl or .parquet file
    #[arg(short = 'o', long, value_name = "PATH")]
    pub(crate) output: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct GrepArgs {
    /// Paths to search, then the query last; `a|b` means a OR b.
    /// With paths from stdin or -l, give only the query.
    #[arg(value_name = "PATH... QUERY", required = true, num_args = 1..)]
    pub(crate) args: Vec<String>,

    /// Case-insensitive
    #[arg(short = 'i', long)]
    pub(crate) ignore_case: bool,

    /// Stop after N matching lines
    #[arg(short = 'n', long, value_name = "N")]
    pub(crate) limit: Option<u64>,

    /// The query is a regular expression
    #[arg(long)]
    pub(crate) regex: bool,

    /// Keep results in file order (one thread)
    #[arg(long)]
    pub(crate) ordered: bool,

    /// Only search files and archive members matching this glob
    #[arg(long, value_name = "GLOB")]
    pub(crate) glob: Option<String>,

    /// Source encoding, e.g. cp1251 (default: detected for each file)
    #[arg(long, value_name = "ENCODING")]
    pub(crate) from: Option<String>,

    /// Write to a file: .csv or .jsonl with file and line number, else only the lines
    #[arg(short = 'o', long, value_name = "PATH")]
    pub(crate) output: Option<PathBuf>,

    /// Overwrite an existing output
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Debug, Args)]
pub(crate) struct LsArgs {
    /// Archives, folders, globs or files
    #[arg(value_name = "PATH")]
    pub(crate) inputs: Vec<String>,

    /// Only files and archive members matching this glob
    #[arg(long, value_name = "GLOB")]
    pub(crate) glob: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct SheetArgs {
    /// Parquet file, or @N from history
    #[arg(value_name = "PATH")]
    pub(crate) input: String,

    /// One or two words to search for in the example queries (default: foo bar)
    #[arg(value_name = "TERM", num_args = 0..=2)]
    pub(crate) terms: Vec<String>,

    /// Main column of the examples (default: the first text column)
    #[arg(short = 'c', long = "column", value_name = "NAME")]
    pub(crate) column: Option<String>,

    /// Columns of the several-columns examples: repeat it, or give a,b,c
    #[arg(short = 'u', long = "use", value_name = "NAMES")]
    pub(crate) multi: Vec<String>,

    /// Only this section (repeatable)
    #[arg(short = 's', long = "section", value_enum, value_name = "SECTION")]
    pub(crate) sections: Vec<Section>,

    /// Copy the sheet to the clipboard
    #[arg(long)]
    pub(crate) copy: bool,

    /// Write the sheet to a file
    #[arg(short = 'o', long, value_name = "PATH")]
    pub(crate) output: Option<PathBuf>,

    /// Run the queries with the `duckdb` executable on PATH: the `basics` section, or those
    /// chosen with -s
    #[arg(long, conflicts_with = "jsonl")]
    pub(crate) run: bool,

    /// Overwrite existing files
    #[arg(long)]
    pub(crate) force: bool,

    /// Don't put the file into the history
    #[arg(long)]
    pub(crate) no_history: bool,
}

/// The sections of a cheat sheet, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Section {
    /// Open DuckDB and name the file t
    Start,
    /// All columns with their types
    Columns,
    /// DESCRIBE, count, first rows, top values
    Basics,
    /// Seeing many columns: .columns, EXCLUDE, COLUMNS(...)
    Wide,
    /// Exact substring in the main column
    Exact,
    /// Exact substring in all columns
    All,
    /// LIKE and ILIKE with %wildcards%
    Like,
    /// Regex OR and AND in the main column
    Regex,
    /// Regex across several columns
    Multi,
    /// Save results to CSV or Parquet
    Save,
}

#[derive(Debug, Args)]
pub(crate) struct TorrentArgs {
    /// .torrent files or folders
    #[arg(value_name = "PATH")]
    pub(crate) inputs: Vec<String>,

    /// Write the listing to a .csv or .jsonl file
    #[arg(short = 'o', long, value_name = "PATH")]
    pub(crate) output: Option<PathBuf>,

    /// Include padding files
    #[arg(long)]
    pub(crate) padding: bool,

    /// Overwrite an existing output
    #[arg(long)]
    pub(crate) force: bool,

    #[cfg(feature = "mongo")]
    #[command(flatten)]
    pub(crate) mongo: MongoArgs,
}

#[derive(Debug, Args)]
pub(crate) struct HistoryArgs {
    /// Number of entries to show
    #[arg(short = 'n', long, value_name = "N", default_value_t = 40)]
    pub(crate) entries: usize,

    /// Delete the history
    #[arg(long)]
    pub(crate) clear: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn search_takes_paths_then_query() {
        let cli = Cli::try_parse_from(["sheen", "search", "./a", "./b", "x|y", "-i"]).unwrap();
        let Command::Search(s) = cli.command else {
            panic!("not search")
        };
        assert_eq!(s.args, ["./a", "./b", "x|y"]);
        assert!(s.ignore_case);
    }

    #[test]
    fn global_flags_after_subcommand() {
        let cli = Cli::try_parse_from(["sheen", "schema", "x.parquet", "--silent", "-j"]).unwrap();
        assert!(cli.global.silent && cli.global.jsonl);
    }

    #[test]
    fn skip_lines_conflicts_with_preamble() {
        let r = Cli::try_parse_from([
            "sheen",
            "convert",
            "a.csv",
            "--skip-lines",
            "3",
            "--preamble",
            "none",
        ]);
        assert!(r.is_err());
    }
}
