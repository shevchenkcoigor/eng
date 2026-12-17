//! The `cache` table: paid or slow results that can be made again, found by a key.
//!
//! The key hashes the inputs together with a version of the prompt or model, so changing
//! the version misses and the old entry ages out. Audio stays a file on disk: the table
//! holds only its file name (relative to a directory the caller owns) and size, and the
//! caller does all file work, so no file IO happens while the database is locked. When the
//! stored size passes [`CACHE_LIMIT`], the entries used least recently are deleted and
//! their file names are returned for the caller to delete.
//!
//! Never put live-chat answers, mistake-analysis results or tokens here: they are not
//! reproducible from inputs or are private. The table is local and is not synced.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::Db;

/// Largest total size of the entries, in bytes. A phrase of speech is about 150 KB of WAV,
/// so this holds well over a thousand phrases; texts are tiny next to it.
pub const CACHE_LIMIT: u64 = 256 * 1024 * 1024;

/// What a cache entry holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A result kept in the table itself, for example JSON.
    Text(String),
    /// A file in the caller's directory: a plain file name (no separators) and its size.
    File { name: String, size: u64 },
}

/// The `kind` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    File,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::File => "file",
        }
    }
}

impl TryFrom<&str> for Kind {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> Result<Self> {
        match value {
            "text" => Ok(Self::Text),
            "file" => Ok(Self::File),
            other => bail!("unknown cache kind {other}"),
        }
    }
}

/// The key for `inputs` under `version` (a prompt or model name with its revision).
///
/// Every part is length-prefixed, so `["ab", "c"]` and `["a", "bc"]` differ.
pub fn key(version: &str, inputs: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in std::iter::once(&version).chain(inputs) {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `base` joined with a cached file `name`.
///
/// # Errors
///
/// Returns an error unless `name` is one plain file name: not empty, no separators, no `.`
/// or `..`, not absolute.
pub fn file_path(base: &Path, name: &str) -> Result<PathBuf> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(part)), None) if part == name && !name.contains('\\') => {
            Ok(base.join(name))
        }
        _ => bail!("bad cache file name {name:?}"),
    }
}

impl Db {
    /// The entry under `key`, marked as just used. For a file entry the caller checks that
    /// the file exists and calls [`Db::cache_remove`] when it does not.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read or written, or holds a bad row.
    pub fn cache_get(&mut self, key: &str) -> Result<Option<Entry>> {
        self.cache_get_at(key, Utc::now().timestamp_millis())
    }

    /// Stores `entry` under `key` and evicts the least recently used entries while the
    /// total size is over [`CACHE_LIMIT`]. The new entry is never evicted by its own put.
    /// Returns the names of the evicted files, for the caller to delete.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written or a file name is not valid.
    pub fn cache_put(&mut self, key: &str, entry: &Entry) -> Result<Vec<String>> {
        self.cache_put_at(key, entry, Utc::now().timestamp_millis(), CACHE_LIMIT)
    }

    /// Deletes the entry under `key`, if any.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written.
    pub fn cache_remove(&mut self, key: &str) -> Result<()> {
        self.0.execute("DELETE FROM cache WHERE key = ?1", [key])?;
        Ok(())
    }

    /// The names of all file entries, to tell stray files in the directory from cached ones.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
    pub fn cache_files(&self) -> Result<HashSet<String>> {
        let mut stmt = self
            .0
            .prepare("SELECT value FROM cache WHERE kind = 'file'")?;
        let names = stmt.query_map([], |r| r.get(0))?;
        Ok(names.collect::<rusqlite::Result<_>>()?)
    }

    /// Makes every cache call fail, to test callers' fallbacks.
    #[cfg(test)]
    pub fn drop_cache_table_for_test(&mut self) {
        self.0.execute_batch("DROP TABLE cache").unwrap();
    }

    fn cache_get_at(&mut self, key: &str, now: i64) -> Result<Option<Entry>> {
        let row: Option<(String, String, i64)> = self
            .0
            .query_row(
                "SELECT kind, value, size FROM cache WHERE key = ?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((kind, value, size)) = row else {
            return Ok(None);
        };
        let entry = match Kind::try_from(kind.as_str())? {
            Kind::Text => Entry::Text(value),
            Kind::File => Entry::File {
                size: u64::try_from(size).context("negative cache size")?,
                name: value,
            },
        };
        self.0.execute(
            "UPDATE cache SET last_used_at = ?2 WHERE key = ?1",
            params![key, now],
        )?;
        Ok(Some(entry))
    }

    fn cache_put_at(
        &mut self,
        key: &str,
        entry: &Entry,
        now: i64,
        limit: u64,
    ) -> Result<Vec<String>> {
        let (kind, value, size) = match entry {
            Entry::Text(text) => (Kind::Text, text.as_str(), text.len()),
            Entry::File { name, size } => {
                file_path(Path::new(""), name)?;
                (Kind::File, name.as_str(), usize::try_from(*size)?)
            }
        };
        let size = i64::try_from(size)?;
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO cache (key, kind, value, size, last_used_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(key) DO UPDATE SET kind = ?2, value = ?3, size = ?4, last_used_at = ?5",
            params![key, kind.as_str(), value, size, now],
        )?;
        let mut total = u64::try_from(tx.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM cache",
            [],
            |r| r.get::<_, i64>(0),
        )?)?;
        let mut files = Vec::new();
        if total > limit {
            let mut oldest = tx.prepare(
                "SELECT key, kind, value, size FROM cache WHERE key <> ?1
                 ORDER BY last_used_at, key",
            )?;
            let rows: Vec<(String, String, String, i64)> = oldest
                .query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?;
            drop(oldest);
            for (old, kind, value, size) in rows {
                if total <= limit {
                    break;
                }
                total -= u64::try_from(size)?;
                if Kind::try_from(kind.as_str())? == Kind::File {
                    files.push(value);
                }
                tx.execute("DELETE FROM cache WHERE key = ?1", [old])?;
            }
        }
        tx.commit()?;
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MIGRATIONS, migrate};
    use super::*;

    fn db() -> Db {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut conn, MIGRATIONS).unwrap();
        Db(conn)
    }

    fn text(s: &str) -> Entry {
        Entry::Text(s.to_owned())
    }

    fn file(name: &str, size: u64) -> Entry {
        Entry::File {
            name: name.to_owned(),
            size,
        }
    }

    #[test]
    fn hit_returns_the_stored_entry() {
        let mut db = db();
        let k = key("explain-1", &["bank", "On the bank."]);
        assert_eq!(db.cache_get(&k).unwrap(), None);
        db.cache_put(&k, &text("card")).unwrap();
        assert_eq!(db.cache_get(&k).unwrap(), Some(text("card")));
        db.cache_remove(&k).unwrap();
        assert_eq!(db.cache_get(&k).unwrap(), None);
    }

    #[test]
    fn a_version_bump_or_other_inputs_miss() {
        let mut db = db();
        db.cache_put(&key("explain-1", &["bank"]), &text("old"))
            .unwrap();
        assert_eq!(db.cache_get(&key("explain-2", &["bank"])).unwrap(), None);
        assert_eq!(db.cache_get(&key("explain-1", &["bank "])).unwrap(), None);
        assert_ne!(key("v", &["ab", "c"]), key("v", &["a", "bc"]));
    }

    #[test]
    fn put_over_the_limit_evicts_the_least_recently_used() {
        let mut db = db();
        db.cache_put_at("a", &text("1234"), 1, 10).unwrap();
        db.cache_put_at("b", &text("1234"), 2, 10).unwrap();
        // A hit refreshes `a`, so `b` is now the oldest.
        db.cache_get_at("a", 3).unwrap();
        db.cache_put_at("c", &text("1234"), 4, 10).unwrap();
        assert_eq!(db.cache_get_at("b", 5).unwrap(), None);
        assert!(db.cache_get_at("a", 5).unwrap().is_some());
        assert!(db.cache_get_at("c", 5).unwrap().is_some());
    }

    #[test]
    fn equal_times_evict_by_key() {
        let mut db = db();
        db.cache_put_at("b", &text("1234"), 1, 10).unwrap();
        db.cache_put_at("a", &text("1234"), 1, 10).unwrap();
        db.cache_put_at("c", &text("1234"), 1, 10).unwrap();
        assert_eq!(db.cache_get_at("a", 2).unwrap(), None);
        assert!(db.cache_get_at("b", 2).unwrap().is_some());
    }

    #[test]
    fn eviction_returns_the_names_of_evicted_files_only() {
        let mut db = db();
        db.cache_put_at("t", &text("1234"), 1, 10).unwrap();
        db.cache_put_at("1", &file("1.wav", 4), 2, 10).unwrap();
        let evicted = db.cache_put_at("2", &file("2.wav", 6), 3, 10).unwrap();
        // The text `t` went first (14 - 4 = 10 fits); it has no file to return.
        assert!(evicted.is_empty());
        assert_eq!(db.cache_get_at("t", 3).unwrap(), None);
        let evicted = db.cache_put_at("3", &file("3.wav", 6), 4, 10).unwrap();
        // 4 + 6 + 6 = 16: `1` then `2` must go.
        assert_eq!(evicted, ["1.wav", "2.wav"]);
    }

    #[test]
    fn re_put_of_a_key_replaces_its_size() {
        let mut db = db();
        db.cache_put_at("a", &text("123456"), 1, 10).unwrap();
        db.cache_put_at("a", &text("12"), 2, 10).unwrap();
        db.cache_put_at("b", &text("12345678"), 3, 10).unwrap();
        // 2 + 8 fits: the old size of `a` is not counted twice.
        assert!(db.cache_get_at("a", 4).unwrap().is_some());
        assert!(db.cache_get_at("b", 4).unwrap().is_some());
    }

    #[test]
    fn a_put_larger_than_the_limit_keeps_only_itself() {
        let mut db = db();
        db.cache_put_at("a", &text("1234"), 1, 10).unwrap();
        db.cache_put_at("f", &file("f.wav", 3), 2, 10).unwrap();
        let evicted = db
            .cache_put_at("big", &text("123456789012"), 3, 10)
            .unwrap();
        assert_eq!(evicted, ["f.wav"]);
        assert_eq!(db.cache_get_at("a", 4).unwrap(), None);
        assert!(db.cache_get_at("big", 4).unwrap().is_some());
    }

    #[test]
    fn an_upsert_can_change_the_kind() {
        let mut db = db();
        db.cache_put("k", &text("x")).unwrap();
        db.cache_put("k", &file("k.wav", 5)).unwrap();
        assert_eq!(db.cache_get("k").unwrap(), Some(file("k.wav", 5)));
        assert_eq!(
            db.cache_files().unwrap(),
            HashSet::from(["k.wav".to_owned()])
        );
        db.cache_put("k", &text("y")).unwrap();
        assert_eq!(db.cache_get("k").unwrap(), Some(text("y")));
        assert!(db.cache_files().unwrap().is_empty());
    }

    #[test]
    fn file_names_are_validated() {
        let base = Path::new("/base");
        assert_eq!(file_path(base, "a.wav").unwrap(), base.join("a.wav"));
        for bad in [
            "",
            ".",
            "..",
            "../a.wav",
            "a/b.wav",
            "/etc/passwd",
            "a\\b.wav",
        ] {
            assert!(file_path(base, bad).is_err(), "{bad:?}");
            assert!(db().cache_put("k", &file(bad, 1)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn migration_5_applies_to_a_database_at_version_4() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..4]).unwrap();
        conn.execute(
            "INSERT INTO items (id, front, back, created_at) VALUES ('i', 'f', 'b', 1)",
            [],
        )
        .unwrap();
        migrate(&mut conn, MIGRATIONS).unwrap();
        let mut db = Db(conn);
        db.cache_put("k", &text("v")).unwrap();
        assert_eq!(db.cache_get("k").unwrap(), Some(text("v")));
        assert_eq!(db.items().unwrap().len(), 1);
    }
}
