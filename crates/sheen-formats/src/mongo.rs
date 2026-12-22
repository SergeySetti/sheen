//! Upserts into MongoDB (feature `mongo`).

use std::time::Duration;

use mongodb::IndexModel;
use mongodb::bson::{Bson, Document, doc};
use mongodb::options::{ClientOptions, IndexOptions};
use mongodb::sync::{Client, Collection};

pub use mongodb::bson;
pub use mongodb::error::Error;

/// Documents per command. Each is small, so this stays far below the server's limits.
const BATCH: usize = 1000;

/// An index to have on the collection.
#[derive(Debug, Clone)]
pub struct Index {
    /// Its name.
    pub name: &'static str,
    /// Its keys, all ascending.
    pub keys: &'static [&'static str],
    /// No two documents with the same keys.
    pub unique: bool,
}

/// One document to insert or update.
#[derive(Debug, Clone)]
pub struct Upsert {
    /// Finds the document.
    pub filter: Document,
    /// The change, with operators such as `$set` and `$setOnInsert`.
    pub update: Document,
}

/// What a write did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Written {
    /// New documents.
    pub inserted: u64,
    /// Documents that were there already.
    pub matched: u64,
}

/// A collection to write to.
#[derive(Debug)]
pub struct Mongo {
    db: mongodb::sync::Database,
    coll: Collection<Document>,
}

impl Mongo {
    /// Connects, and creates the indexes that are missing. Fails after 10 seconds without a
    /// server.
    pub fn open(
        uri: &str,
        database: &str,
        collection: &str,
        indexes: &[Index],
    ) -> Result<Self, Error> {
        let mut opts = ClientOptions::parse(uri).run()?;
        opts.server_selection_timeout = Some(Duration::from_secs(10));
        opts.app_name.get_or_insert_with(|| "sheen".into());
        let db = Client::with_options(opts)?.database(database);
        let coll = db.collection(collection);
        for i in indexes {
            let keys: Document = i
                .keys
                .iter()
                .map(|k| (k.to_string(), Bson::Int32(1)))
                .collect();
            let options = IndexOptions::builder()
                .name(i.name.to_string())
                .unique(i.unique.then_some(true))
                .build();
            coll.create_index(IndexModel::builder().keys(keys).options(options).build())
                .run()?;
        }
        Ok(Self { db, coll })
    }

    /// Upserts all of `ops`, in batches. Uses the `update` command, which every server version
    /// knows (the driver's own bulk write needs MongoDB 8).
    pub fn upsert(&self, ops: &[Upsert]) -> Result<Written, Error> {
        let mut w = Written::default();
        for batch in ops.chunks(BATCH) {
            let r = self
                .db
                .run_command(command(self.coll.name(), batch))
                .run()?;
            w = add(w, &r).map_err(Error::custom)?;
        }
        Ok(w)
    }

    /// Updates every document that `filter` finds; returns how many changed.
    pub fn update_all(&self, filter: Document, update: Document) -> Result<u64, Error> {
        Ok(self.coll.update_many(filter, update).run()?.modified_count)
    }
}

fn command(collection: &str, ops: &[Upsert]) -> Document {
    let updates: Vec<Bson> = ops
        .iter()
        .map(|o| doc! { "q": &o.filter, "u": &o.update, "upsert": true }.into())
        .collect();
    doc! { "update": collection, "updates": updates, "ordered": false }
}

/// Adds the server's answer to `w`. A command can succeed while some of its writes failed.
fn add(w: Written, reply: &Document) -> Result<Written, String> {
    let bad = reply.get_array("writeErrors").map_or(&[][..], |v| &v[..]);
    if let Some(first) = bad.first() {
        let why = first
            .as_document()
            .and_then(|d| d.get_str("errmsg").ok())
            .unwrap_or("unknown error");
        return Err(format!("{} documents were not written: {why}", bad.len()));
    }
    if let Ok(d) = reply.get_document("writeConcernError") {
        return Err(d.get_str("errmsg").unwrap_or("write concern").to_string());
    }
    let n = reply
        .get("n")
        .and_then(|n| n.as_i64().or_else(|| n.as_i32().map(i64::from)))
        .unwrap_or(0) as u64;
    let inserted = reply.get_array("upserted").map_or(0, Vec::len) as u64;
    Ok(Written {
        inserted: w.inserted + inserted,
        matched: w.matched + n.saturating_sub(inserted),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_answers() {
        let op = Upsert {
            filter: doc! { "a": 1 },
            update: doc! { "$set": { "b": 2 } },
        };
        assert_eq!(
            command("c", &[op]),
            doc! { "update": "c", "ordered": false, "updates": [
                { "q": { "a": 1 }, "u": { "$set": { "b": 2 } }, "upsert": true }
            ] }
        );
        let one = Written {
            inserted: 1,
            matched: 1,
        };
        let reply = doc! { "n": 3, "nModified": 0, "upserted": [{ "index": 0, "_id": 1 }] };
        let w = add(one, &reply).unwrap();
        assert_eq!((w.inserted, w.matched), (2, 3));
        let bad = doc! { "n": 0, "writeErrors": [{ "index": 0, "errmsg": "no" }] };
        assert_eq!(
            add(one, &bad).unwrap_err(),
            "1 documents were not written: no"
        );
    }
}
