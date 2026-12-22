//! `--mongo-db`: saves the results of `torrent` and `analyze` to MongoDB (feature `mongo`).
//! Running again adds nothing twice: documents are found by their unique key.

use std::path::Path;

use anyhow::Context;
use serde_json::Value;
use sheen_formats::mongo::bson::{Bson, DateTime, Document, doc};
use sheen_formats::mongo::{Index, Mongo, Upsert, Written};
use sheen_torrent::{Torrent, human_size};

use crate::cli::MongoArgs;
use crate::ui::Ui;

const LOCAL: &str = "mongodb://localhost:27017";

/// `--mongo-uri`, else `MONGO_URI` from the environment, else from `.env` in the current
/// folder, else the local server.
fn uri(args: &MongoArgs) -> String {
    args.mongo_uri
        .clone()
        .or_else(|| std::env::var("MONGO_URI").ok().filter(|v| !v.is_empty()))
        .or_else(|| dotenv(&std::fs::read_to_string(".env").ok()?, "MONGO_URI"))
        .unwrap_or_else(|| LOCAL.into())
}

/// The value of `key` in the text of a `.env` file.
fn dotenv(text: &str, key: &str) -> Option<String> {
    text.trim_start_matches('\u{FEFF}').lines().find_map(|l| {
        let (k, v) = l.trim().split_once('=')?;
        if k.strip_prefix("export ").unwrap_or(k).trim() != key {
            return None;
        }
        let v = v.trim();
        let bare = ['"', '\'']
            .iter()
            .find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q));
        Some(bare.unwrap_or(v).to_string())
    })
}

fn save(
    args: &MongoArgs,
    collection: &str,
    indexes: &[Index],
    ops: &[Upsert],
    ui: Ui,
    after: impl FnOnce(&Mongo) -> Result<(), sheen_formats::mongo::Error>,
) -> anyhow::Result<()> {
    let Some(db) = &args.mongo_db else {
        return Ok(());
    };
    let collection = args.mongo_collection.as_deref().unwrap_or(collection);
    // The address may hold a password: it is not shown.
    let write = || -> Result<Written, sheen_formats::mongo::Error> {
        let m = Mongo::open(&uri(args), db, collection, indexes)?;
        let w = m.upsert(ops)?;
        after(&m)?;
        Ok(w)
    };
    let w = write().context("MongoDB")?;
    ui.info(format!(
        "MongoDB {db}.{collection}: {} inserted, {} already there",
        w.inserted, w.matched
    ));
    Ok(())
}

/// One document per file of each torrent, found by info-hash and path.
pub(crate) fn torrents(
    args: &MongoArgs,
    torrents: &[Torrent],
    padding: bool,
    ui: Ui,
) -> anyhow::Result<()> {
    let now = DateTime::now();
    let ops: Vec<Upsert> = torrents
        .iter()
        .flat_map(|t| torrent_ops(t, padding, now))
        .collect();
    let index = Index {
        name: "info_hash_path_unique",
        keys: &["info_hash", "path"],
        unique: true,
    };
    save(args, "torrent_files", &[index], &ops, ui, |m| {
        // Documents from before magnet links were known.
        for t in torrents {
            m.update_all(
                doc! { "info_hash": t.info_hash(), "magnet": "" },
                doc! { "$set": { "magnet": t.magnet() } },
            )?;
        }
        Ok(())
    })
}

fn torrent_ops(t: &Torrent, padding: bool, now: DateTime) -> Vec<Upsert> {
    let magnet = t.magnet();
    t.files
        .iter()
        .filter(|f| padding || !f.padding)
        .enumerate()
        .map(|(i, f)| {
            let mut d = doc! {
                "torrent_name": &t.name,
                "file_index": i as i64,
                "size_bytes": i64::try_from(f.size).unwrap_or(i64::MAX),
                "size_human": human_size(f.size),
                "magnet": &magnet,
                "added_at": now,
            };
            if let Some(h) = &t.hash_v2 {
                d.insert("info_hash_v2", h);
            }
            Upsert {
                filter: doc! { "info_hash": t.info_hash(), "path": &f.path },
                update: doc! { "$setOnInsert": d },
            }
        })
        .collect()
}

/// One document per Parquet file, found by its full path. `reports` are those of `analyze`.
pub(crate) fn parquet_files(args: &MongoArgs, reports: &[Value], ui: Ui) -> anyhow::Result<()> {
    if args.mongo_db.is_none() {
        return Ok(());
    }
    let now = DateTime::now();
    let host = host();
    let ops: Vec<Upsert> = reports
        .iter()
        .filter(|r| r["kind"] == "parquet")
        .map(|r| parquet_op(r, &host, now))
        .collect();
    if ops.is_empty() {
        ui.info("MongoDB: nothing saved (only Parquet files are)");
        return Ok(());
    }
    let indexes = [
        Index {
            name: "path_unique",
            keys: &["path"],
            unique: true,
        },
        // Which files have column X?
        Index {
            name: "column_name",
            keys: &["columns.name"],
            unique: false,
        },
    ];
    save(args, "parquet_files", &indexes, &ops, ui, |_| Ok(()))
}

fn parquet_op(r: &Value, host: &str, now: DateTime) -> Upsert {
    let shown = r["path"].as_str().unwrap_or_default();
    // The same file named from another folder is the same document.
    let full = std::path::absolute(shown).unwrap_or_else(|_| shown.into());
    let text = |p: Option<&Path>| p.map(|p| p.display().to_string()).unwrap_or_default();
    let path = text(Some(&full));
    let columns: Vec<Bson> = r["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            doc! {
                "name": c["name"].as_str(),
                "type": c["type"].as_str(),
                "nullable": c["nullable"].as_bool(),
            }
            .into()
        })
        .collect();
    let size = r["size_bytes"].as_u64().unwrap_or(0);
    let set: Document = doc! {
        "file_name": text(full.file_name().map(Path::new)),
        "dir": text(full.parent()),
        "host": host,
        "size_bytes": size as i64,
        "size_human": human_size(size),
        "num_rows": r["num_rows"].as_i64(),
        "row_groups": r["row_groups"].as_i64(),
        "created_by": r["created_by"].as_str(),
        "num_columns": columns.len() as i64,
        "columns": columns,
        "encoding": "utf-8",
        "analyzed_at": now,
    };
    Upsert {
        filter: doc! { "path": path },
        update: doc! { "$set": set, "$setOnInsert": { "added_at": now } },
    }
}

fn host() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|v| std::env::var(v).ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_values() {
        let t = "\u{FEFF}# c\nA=1\nexport MONGO_URI = \"mongodb://u:p=1@h\"\nMONGO_URI=x\n";
        assert_eq!(dotenv(t, "MONGO_URI").unwrap(), "mongodb://u:p=1@h");
        assert_eq!(dotenv(t, "A").unwrap(), "1");
        assert_eq!(dotenv(t, "B"), None);
    }

    #[test]
    fn torrent_documents() {
        let data = b"d4:infod6:lengthi1536e4:name1:a12:piece lengthi1eee";
        let t = Torrent::parse(data, "", &|_, _| None).unwrap();
        let ops = torrent_ops(&t, false, DateTime::from_millis(0));
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].filter.get_str("path"), Ok("a"));
        let d = ops[0].update.get_document("$setOnInsert").unwrap();
        assert_eq!(d.get_i64("size_bytes"), Ok(1536));
        assert_eq!(d.get_str("size_human"), Ok("1.5 KiB"));
        // The filter's fields are set by the server; naming them twice is an error.
        assert!(!d.contains_key("path") && !d.contains_key("info_hash"));
    }
}
